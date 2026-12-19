import { DownloadIcon, MicIcon, SettingsIcon, SquareIcon, XIcon } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { client } from "~/api/client";
import type { VoiceModelInfo } from "~/api/types";
import { type Translate, useT } from "~/i18n";
import { type RecordingSession, startRecording, stitchTranscript } from "~/lib/audioRecorder";
import { binding, formatShortcut, matchesCommand, releasesShortcut, useBinding } from "~/lib/keyboard";
import { cn, isMac, overlayOpen } from "~/lib/utils";
import { actions, useIsLocalDesktop, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { Button } from "../ui/button";
import { Popover, PopoverPopup, PopoverTrigger, Tip } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { composerControlClass } from "./OptionPicker";

export interface TranscriptSpan {
  start: number;
  text: string;
}

export function formatVoiceSize(bytes: number) {
  if (bytes > 0 && bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  const mb = bytes / (1024 * 1024);
  if (mb >= 1000) return `${(mb / 1024).toFixed(1)} GB`;
  return `${Math.max(1, Math.round(mb))} MB`;
}

const KNOWN_MODELS = ["qwen3-asr-1.7b", "qwen3-asr", "funasr-nano", "sense-voice"] as const;
type KnownModel = (typeof KNOWN_MODELS)[number];

function known(id: string): id is KnownModel {
  return (KNOWN_MODELS as readonly string[]).includes(id);
}

export function voiceModelLabel(t: Translate, model: Pick<VoiceModelInfo, "id" | "name">) {
  return known(model.id) ? t(`voice.model.${model.id}`) : model.name;
}

export function voiceModelDescription(t: Translate, model: Pick<VoiceModelInfo, "id" | "description">) {
  return known(model.id) ? t(`voice.model.${model.id}.desc`) : model.description;
}

export function voiceProgressLabel(t: Translate, stage: string | undefined) {
  if (stage === "moving") return t("voice.moving");
  return t(stage?.startsWith("extracting") ? "voice.extracting" : "voice.downloading");
}

const HOLD_MS = 300;

function formatClock(seconds: number) {
  const mins = Math.floor(seconds / 60);
  const secs = seconds % 60;
  return `${mins}:${String(secs).padStart(2, "0")}`;
}

export function VoiceButton({
  disabled,
  contextTerms,
  onTranscript,
}: {
  disabled?: boolean;
  contextTerms?: string[];
  onTranscript: (text: string, previous?: TranscriptSpan) => TranscriptSpan | null;
}) {
  const t = useT();
  const shortcutLabel = formatShortcut(useBinding("voiceHold"));
  const voice = useStore((s) => s.voice);
  const progress = useStore((s) => s.voiceProgress);
  const localDesktop = useIsLocalDesktop();
  const [phase, setPhase] = useState<"idle" | "starting" | "recording" | "transcribing">("idle");
  const [elapsed, setElapsed] = useState(0);
  const [level, setLevel] = useState(0);
  const [inFlight, setInFlight] = useState(0);
  const [setupOpen, setSetupOpen] = useState(false);
  const [cleaning, setCleaning] = useState(false);
  const recorderRef = useRef<RecordingSession | null>(null);
  const requestRef = useRef<AbortController | null>(null);
  const timerRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const sessionIdRef = useRef(0);
  const queueRef = useRef<Promise<void>>(Promise.resolve());
  const emittedAnyRef = useRef(false);
  const insertedAnyRef = useRef(false);
  const hadErrorRef = useRef(false);
  const sessionRawRef = useRef("");
  const sessionSpanRef = useRef<TranscriptSpan | null>(null);
  const skipCleanupRef = useRef<(() => void) | null>(null);
  const pressedAtRef = useRef(0);
  const holdRef = useRef<{ startedAt: number; pointerId: number | null; shortcut: string } | null>(null);
  const contextTermsRef = useRef(contextTerms);
  contextTermsRef.current = contextTerms;

  const stopTimer = useCallback(() => {
    if (timerRef.current) {
      clearInterval(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  const releaseRecording = useCallback(() => {
    holdRef.current = null;
    sessionIdRef.current += 1;
    skipCleanupRef.current?.();
    requestRef.current?.abort();
    requestRef.current = null;
    stopTimer();
    recorderRef.current?.cancel();
    recorderRef.current = null;
  }, [stopTimer]);

  const cancel = useCallback(() => {
    releaseRecording();
    setPhase("idle");
    setElapsed(0);
    setLevel(0);
    setInFlight(0);
  }, [releaseRecording]);

  const cleanUpUtterance = useCallback(
    async (sessionId: number, rawText: string) => {
      setCleaning(true);
      const controller = new AbortController();
      try {
        const skipped = new Promise<null>((resolve) => {
          skipCleanupRef.current = () => {
            controller.abort();
            resolve(null);
          };
        });
        let timedOut = false;
        const timeout = new Promise<null>((resolve) => {
          const id = setTimeout(() => {
            timedOut = true;
            controller.abort();
            resolve(null);
          }, 18_000);
          controller.signal.addEventListener("abort", () => clearTimeout(id), { once: true });
        });
        const terms = contextTermsRef.current;
        const request = client()
          .request(
            "voice.cleanup",
            terms && terms.length > 0 ? { text: rawText, contextTerms: terms } : { text: rawText },
            { signal: controller.signal },
          )
          .catch((error: unknown) => {
            if (controller.signal.aborted) return null;
            throw error;
          });
        const result = await Promise.race([request, skipped, timeout]);
        if (timedOut && sessionIdRef.current === sessionId) {
          toast.info(t("voice.cleanupKeptOriginal"));
          return;
        }
        if (!result || sessionIdRef.current !== sessionId) return;
        if (result.fallbackReason) {
          toast.info(t("voice.cleanupKeptOriginal"));
          return;
        }
        const polished = result.text.trim();
        const span = sessionSpanRef.current;
        if (result.changed && polished && span) {
          const updated = onTranscript(polished, span);
          if (updated) {
            sessionSpanRef.current = updated;
            toast.info(t("voice.polished"), {
              label: t("voice.undoPolish"),
              onClick: () => {
                onTranscript(rawText, updated);
              },
            });
          }
        }
      } catch (error) {
        if (sessionIdRef.current === sessionId && !controller.signal.aborted) {
          toast.error(errorMessage(error));
        }
      } finally {
        skipCleanupRef.current = null;
        setCleaning(false);
      }
    },
    [onTranscript, t],
  );

  const enqueueSegment = useCallback(
    (sessionId: number, base64: string, overlapped: boolean) => {
      setInFlight((count) => count + 1);
      const task = queueRef.current.then(async () => {
        if (sessionIdRef.current !== sessionId) return;
        try {
          const terms = contextTermsRef.current;
          const result = await client().request(
            "voice.transcribe",
            terms && terms.length > 0 ? { audioBase64: base64, contextTerms: terms } : { audioBase64: base64 },
          );
          if (sessionIdRef.current !== sessionId) return;
          const piece = result.text.trim();
          if (piece) {
            insertedAnyRef.current = true;
            const prevRaw = sessionRawRef.current;
            const nextRaw = stitchTranscript(prevRaw, piece, overlapped);
            sessionRawRef.current = nextRaw;
            if (sessionSpanRef.current) {
              const updated = onTranscript(nextRaw, sessionSpanRef.current);
              if (updated) {
                sessionSpanRef.current = updated;
              } else {
                // User already edited the draft mid-recording; append only the newly recognised piece.
                sessionSpanRef.current = onTranscript(piece);
                sessionRawRef.current = piece;
              }
            } else {
              sessionSpanRef.current = onTranscript(nextRaw);
            }
          }
        } catch (error) {
          if (sessionIdRef.current !== sessionId) return;
          hadErrorRef.current = true;
          toast.error(errorMessage(error));
        } finally {
          if (sessionIdRef.current === sessionId) {
            setInFlight((count) => Math.max(0, count - 1));
          }
        }
      });
      queueRef.current = task;
      return task;
    },
    [onTranscript],
  );

  const stopAndTranscribe = useCallback(async () => {
    const active = recorderRef.current;
    if (!active) return;
    const sessionId = sessionIdRef.current;
    recorderRef.current = null;
    holdRef.current = null;
    stopTimer();
    setPhase("transcribing");
    setLevel(0);
    try {
      const recording = await active.stop();
      if (sessionIdRef.current !== sessionId) return;
      if (!recording.complete) toast.info(t("voice.cutShort"));
      // Keep voiced trailing fragments after an earlier cut; only apply the 250ms minimum to whole clips.
      if (recording.base64 && (emittedAnyRef.current || recording.durationMs >= 250)) {
        enqueueSegment(sessionId, recording.base64, recording.overlapped);
      }
      await queueRef.current;
      if (sessionIdRef.current !== sessionId) return;
      const fullRaw = sessionRawRef.current.trim();
      if (fullRaw && useStore.getState().voice?.cleanup) {
        await cleanUpUtterance(sessionId, fullRaw);
        if (sessionIdRef.current !== sessionId) return;
      }
      if (!insertedAnyRef.current && !hadErrorRef.current) {
        toast.info(t(recording.capturedMs === 0 ? "voice.noAudio" : recording.heardSpeech ? "voice.empty" : "voice.silent"));
      }
    } catch (error) {
      if (sessionIdRef.current === sessionId) {
        toast.error(errorMessage(error));
      }
    } finally {
      if (sessionIdRef.current === sessionId) {
        setPhase("idle");
        setElapsed(0);
        setInFlight(0);
      }
    }
  }, [cleanUpUtterance, enqueueSegment, stopTimer, t]);

  const begin = useCallback(async () => {
    if (disabled || phase !== "idle" || requestRef.current) return;
    const sessionId = sessionIdRef.current + 1;
    sessionIdRef.current = sessionId;
    emittedAnyRef.current = false;
    insertedAnyRef.current = false;
    hadErrorRef.current = false;
    sessionRawRef.current = "";
    sessionSpanRef.current = null;
    queueRef.current = Promise.resolve();
    setInFlight(0);

    if (voice?.mode === "local" || (voice?.cleanup && voice.cleanupProvider === "local")) {
      const terms = contextTermsRef.current;
      void client()
        .request("voice.warmup", terms && terms.length > 0 ? { contextTerms: terms } : {})
        .catch(() => undefined);
    }

    const request = new AbortController();
    requestRef.current = request;
    setPhase("starting");
    try {
      const session = await startRecording(request.signal, setLevel, (segment) => {
        if (segment.base64 && segment.durationMs >= 250) {
          emittedAnyRef.current = true;
          enqueueSegment(sessionId, segment.base64, segment.overlapped);
        }
      });
      if (request.signal.aborted || sessionIdRef.current !== sessionId) {
        session.cancel();
        return;
      }
      recorderRef.current = session;
      setElapsed(0);
      setPhase("recording");
      const started = Date.now();
      timerRef.current = setInterval(() => {
        setElapsed(Math.floor((Date.now() - started) / 1000));
      }, 250);
    } catch (error) {
      if (!request.signal.aborted && sessionIdRef.current === sessionId) {
        holdRef.current = null;
        setPhase("idle");
        toast.error(
          error instanceof DOMException && error.name === "TimeoutError"
            ? t("voice.noAudio")
            : error instanceof Error
              ? error.message
              : t("voice.micDenied"),
        );
      }
    } finally {
      if (requestRef.current === request) requestRef.current = null;
    }
  }, [disabled, enqueueSegment, phase, t, voice?.mode]);

  useEffect(() => releaseRecording, [releaseRecording]);

  useEffect(() => {
    if (phase !== "starting" && phase !== "recording" && !cleaning) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      if (phase === "starting" || phase === "recording") cancel();
      else skipCleanupRef.current?.();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [phase, cleaning, cancel]);

  // Tap to start or stop; hold for at least HOLD_MS and release to transcribe.
  const press = (pointerId: number | null) => {
    const hold = holdRef.current;
    // A new primary pointer means the previous one ended, even if its release never arrived.
    const held = hold !== null && (pointerId === null || hold.pointerId === null);
    if (phase === "recording") {
      if (!held) void stopAndTranscribe();
      return;
    }
    if (phase === "starting") {
      // The second press of a double click must not undo the first.
      if (!held && performance.now() - pressedAtRef.current >= HOLD_MS) cancel();
      return;
    }
    if (phase !== "idle" || requestRef.current || disabled || !voice?.ready) return;
    pressedAtRef.current = performance.now();
    holdRef.current = { startedAt: pressedAtRef.current, pointerId, shortcut: binding("voiceHold") };
    void begin();
  };
  const release = (interrupted = false) => {
    const hold = holdRef.current;
    if (!hold) return;
    holdRef.current = null;
    const held = performance.now() - hold.startedAt >= HOLD_MS;
    if (!held && (!interrupted || hold.pointerId !== null)) return;
    if (recorderRef.current) void stopAndTranscribe();
    else cancel();
  };
  const pressRef = useRef(press);
  const releaseRef = useRef(release);
  useEffect(() => {
    pressRef.current = press;
    releaseRef.current = release;
  });

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229 || event.defaultPrevented || !matchesCommand(event, "voiceHold")) return;
      event.preventDefault();
      if (!event.repeat && !overlayOpen()) pressRef.current(null);
    };
    const onKeyUp = (event: KeyboardEvent) => {
      const hold = holdRef.current;
      if (hold?.pointerId === null && releasesShortcut(event, hold.shortcut)) releaseRef.current();
    };
    const onPointerUp = (event: PointerEvent) => {
      if (holdRef.current?.pointerId === event.pointerId) releaseRef.current();
    };
    const onPointerCancel = (event: PointerEvent) => {
      if (holdRef.current?.pointerId === event.pointerId) releaseRef.current(true);
    };
    const onBlur = () => releaseRef.current(true);
    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("keyup", onKeyUp, true);
    window.addEventListener("pointerup", onPointerUp, true);
    window.addEventListener("pointercancel", onPointerCancel, true);
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("keyup", onKeyUp, true);
      window.removeEventListener("pointerup", onPointerUp, true);
      window.removeEventListener("pointercancel", onPointerCancel, true);
      window.removeEventListener("blur", onBlur);
    };
  }, []);

  const installing = !!voice?.installing || (!!progress && !progress.done);
  const ready = !!voice?.ready;
  const activeModel = voice?.models?.find((model) => model.id === voice.activeModelId);
  const percent = progress && progress.totalBytes > 0 ? Math.min(100, Math.round((progress.downloadedBytes / progress.totalBytes) * 100)) : 0;
  // Voice is set up on the computer running Verre, so elsewhere the button waits until it works.
  const installable = localDesktop && voice?.supported !== false;
  if (phase === "idle" && !ready && !installing && !installable) return null;

  const recording =
    phase === "recording" ? (
      <div className="inline-flex h-7 shrink-0 items-center gap-1 rounded-full border border-destructive/35 bg-destructive/10 ps-2 pe-1 text-xs tabular-nums text-destructive-foreground">
        <span
          className="size-2 shrink-0 rounded-full bg-destructive transition-transform"
          style={{ transform: `scale(${0.85 + level * 0.55})` }}
        />
        <span className="min-w-7 text-center">{formatClock(elapsed)}</span>
        {inFlight > 0 ? <Spinner className="size-3 text-destructive-foreground/75" /> : null}
        <Tip label={t("voice.finish")}>
          <button
            type="button"
            aria-label={t("voice.finish")}
            onClick={() => void stopAndTranscribe()}
            className="inline-flex size-5 cursor-pointer items-center justify-center rounded-full bg-destructive text-white hover:bg-destructive/90"
          >
            <SquareIcon className="size-2.5 fill-current" />
          </button>
        </Tip>
        <Tip label={t("common.cancel")}>
          <button
            type="button"
            aria-label={t("common.cancel")}
            onClick={cancel}
            className="inline-flex size-5 cursor-pointer items-center justify-center rounded-full text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <XIcon className="size-3" />
          </button>
        </Tip>
      </div>
    ) : phase === "transcribing" ? (
      <span className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2 text-xs text-muted-foreground">
        <Spinner className="size-3.5" />
        <span className="max-sm:hidden">{t(cleaning ? "voice.cleaning" : "voice.transcribing")}</span>
      </span>
    ) : null;

  if (ready || phase !== "idle") {
    const label = t(phase === "starting" ? "common.cancel" : "voice.dictate");
    // The button stays mounted while recording: iOS sends a touch's pointerup to the element it
    // started on, so unmounting it under the finger would lose the release.
    return (
      <>
        {recording}
        <Tip label={shortcutLabel && phase !== "starting" ? `${label} · ${shortcutLabel}` : label}>
          <button
            type="button"
            hidden={recording !== null}
            disabled={disabled && phase === "idle"}
            aria-label={label}
            onPointerDown={(event) => {
              if (event.button !== 0 || !event.isPrimary) return;
              event.preventDefault();
              pressRef.current(event.pointerId);
            }}
            onClick={(event) => {
              if (event.detail !== 0) return;
              if (phase === "starting") cancel();
              else void begin();
            }}
            onContextMenu={(event) => event.preventDefault()}
            className={cn(composerControlClass, "touch-none px-1.5 select-none")}
          >
            {phase === "starting" ? <Spinner className="size-3.5" /> : <MicIcon />}
          </button>
        </Tip>
      </>
    );
  }

  return (
    <Popover
      open={setupOpen}
      onOpenChange={(next) => {
        setSetupOpen(next);
        if (next) void actions.refreshVoice();
      }}
    >
      <Tip label={installing ? `${t("voice.installing")} ${percent}%` : t("voice.dictate")}>
        <PopoverTrigger disabled={disabled} className={cn(composerControlClass, "px-1.5")} aria-label={t("voice.dictate")}>
          {installing ? <Spinner className="size-3.5" /> : <MicIcon />}
        </PopoverTrigger>
      </Tip>
      <PopoverPopup side="top" align="end" className="w-72 p-3">
        <div className="flex flex-col gap-2.5">
          <div className="flex items-center justify-between gap-2">
            <span className="text-sm font-medium text-foreground">{t("voice.title")}</span>
            {voice?.downloadBytes ? (
              <span className="text-xs tabular-nums text-muted-foreground">{formatVoiceSize(voice.downloadBytes)}</span>
            ) : null}
          </div>
          <div className="text-xs text-muted-foreground">{activeModel ? voiceModelLabel(t, activeModel) : (voice?.modelName ?? "")}</div>
          {installing ? (
            <div className="flex flex-col gap-1.5">
              <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                <div className="h-full bg-primary transition-[width]" style={{ width: `${percent}%` }} />
              </div>
              <div className="flex items-center justify-between text-[11px] tabular-nums text-muted-foreground">
                <span>{voiceProgressLabel(t, progress?.stage)}</span>
                <span>{percent}%</span>
              </div>
            </div>
          ) : (
            <div className="flex items-center gap-2">
              {localDesktop && voice?.supported !== false ? (
                <Button
                  size="sm"
                  className="flex-1"
                  onClick={() => {
                    void actions.installVoice(voice?.activeModelId).then((ok) => {
                      if (ok) setSetupOpen(false);
                    });
                  }}
                >
                  <DownloadIcon />
                  {t("voice.download")}
                </Button>
              ) : null}
              <Button
                size="sm"
                variant="outline"
                onClick={() => {
                  setSetupOpen(false);
                  actions.navigate({ view: "settings", section: "voice" });
                }}
              >
                <SettingsIcon />
                {t("sidebar.settings")}
              </Button>
            </div>
          )}
          <div className="text-[11px] text-muted-foreground/80">
            {t("voice.osTip", { key: isMac ? "Fn Fn" : "Win + H" })}
          </div>
        </div>
      </PopoverPopup>
    </Popover>
  );
}
