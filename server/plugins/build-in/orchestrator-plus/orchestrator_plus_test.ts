import { __getRegisteredPlugin } from "cursor-byok:plugin";
import "./main.ts";

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

Deno.test("Orchestrator++ exposes only the read-only Antigravity integration", () => {
  const plugin = __getRegisteredPlugin();
  assert(plugin.providers.length === 0, "Orchestrator++ must not register providers");
  assert((plugin.resources ?? []).length === 0, "Orchestrator++ must not register resources");

  const integration = plugin.integrations?.[0];
  assert(integration?.id === "antigravity", "integration id must be antigravity");
  assert(integration.actions.length === 2, "only status and takeover-status are exposed");
  assert(
    integration.actions.map((action) => action.id).join(",") === "status,takeover-status",
    "integration actions must stay read-only",
  );
  assert(
    integration.actions.every((action) => action.destructive !== true),
    "read-only integration actions must never be destructive",
  );
});
