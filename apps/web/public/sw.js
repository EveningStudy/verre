// Shows Verre's push notifications. Registered only after a paired device turns them on; it
// caches nothing and never handles page requests.

self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch {
    data = {};
  }
  const threadId = typeof data.threadId === "string" ? data.threadId : null;
  event.waitUntil(
    self.registration.showNotification(typeof data.title === "string" && data.title ? data.title : "Verre", {
      body: typeof data.body === "string" ? data.body : "",
      tag: threadId || "verre",
      // A thread keeps one notification. Without this the browser swaps in the new text silently, so
      // a question would go unnoticed behind an earlier "finished".
      renotify: true,
      icon: "/icon-192.png",
      data: { threadId },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const threadId = event.notification.data?.threadId ?? null;
  const path = threadId ? `/t/${encodeURIComponent(threadId)}` : "/";
  event.waitUntil(
    (async () => {
      const windows = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      const open = windows.find((client) => "focus" in client);
      if (open) {
        await open.focus();
        if (threadId) open.postMessage({ type: "verre:open-thread", threadId });
        return;
      }
      await self.clients.openWindow(new URL(path, self.location.origin).href);
    })(),
  );
});
