import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

const doubles = installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

async function loadSync() {
  loader.invalidateAll();
  return loader.load("/src/shared/store/windowSync.ts");
}

test("parseWindowSyncMessage accepts valid theme, locale, and developerMode payloads and rejects invalid shapes", async () => {
  const { parseWindowSyncMessage } = await loadSync();
  assert.deepEqual(parseWindowSyncMessage({ kind: "theme", theme: "default-light" }), { kind: "theme", theme: "default-light" });
  assert.deepEqual(parseWindowSyncMessage({ kind: "locale", preference: "zh-CN" }), { kind: "locale", preference: "zh-CN" });
  assert.deepEqual(parseWindowSyncMessage({ kind: "locale", preference: "system" }), { kind: "locale", preference: "system" });
  assert.deepEqual(parseWindowSyncMessage({ kind: "developerMode", enabled: true }), { kind: "developerMode", enabled: true });

  for (const invalid of [
    null,
    undefined,
    "theme",
    42,
    { kind: "theme", theme: "neon" },
    { kind: "locale", preference: "fr-FR" },
    { kind: "developerMode", enabled: "true" },
    { kind: "unknown", value: 1 },
  ]) {
    assert.equal(parseWindowSyncMessage(invalid), null);
  }
});

test("broadcastWindowSync persists a timestamped payload to the storage bridge", async () => {
  const { broadcastWindowSync, WINDOW_SYNC_STORAGE_KEY } = await loadSync();
  broadcastWindowSync({ kind: "theme", theme: "default-dark" });
  const raw = doubles.storage.get(WINDOW_SYNC_STORAGE_KEY);
  assert.ok(raw, "payload written to localStorage fallback");
  const parsed = JSON.parse(raw);
  assert.equal(parsed.kind, "theme");
  assert.equal(parsed.theme, "default-dark");
  assert.equal(typeof parsed.ts, "number");
});

test("subscribeWindowSync reacts to matching storage events and ignores unrelated or malformed ones", async () => {
  const { subscribeWindowSync, WINDOW_SYNC_STORAGE_KEY } = await loadSync();
  const listeners = new Set();
  const originalAdd = globalThis.window.addEventListener;
  const originalRemove = globalThis.window.removeEventListener;
  globalThis.window.addEventListener = (type, fn) => { if (type === "storage") listeners.add(fn); };
  globalThis.window.removeEventListener = (type, fn) => { if (type === "storage") listeners.delete(fn); };

  const received = [];
  const unsubscribe = subscribeWindowSync((message) => received.push(message));
  try {
    const emit = (event) => { for (const fn of listeners) fn(event); };
    emit({ key: "other-key", newValue: JSON.stringify({ kind: "theme", theme: "default-light" }) });
    emit({ key: WINDOW_SYNC_STORAGE_KEY, newValue: "{not json" });
    emit({ key: WINDOW_SYNC_STORAGE_KEY, newValue: JSON.stringify({ kind: "locale", preference: "ru-RU", ts: 1 }) });
    emit({ key: WINDOW_SYNC_STORAGE_KEY, newValue: JSON.stringify({ kind: "developerMode", enabled: true, ts: 2 }) });
    emit({ key: WINDOW_SYNC_STORAGE_KEY, newValue: JSON.stringify({ kind: "theme", theme: "bad-theme", ts: 3 }) });

    assert.deepEqual(received, [
      { kind: "locale", preference: "ru-RU" },
      { kind: "developerMode", enabled: true },
    ]);
  } finally {
    unsubscribe();
    globalThis.window.addEventListener = originalAdd;
    globalThis.window.removeEventListener = originalRemove;
  }
  assert.equal(listeners.size, 0, "unsubscribe removes the storage listener");
});
