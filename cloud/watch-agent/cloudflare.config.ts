import { bindings, defineConfig, exports, triggers } from "cf/config";

const traceDestinations = (process.env.OTEL_TRACE_DESTINATIONS ?? "")
  .split(",")
  .map((s) => s.trim())
  .filter(Boolean);

const logDestinations = (process.env.OTEL_LOG_DESTINATIONS ?? "")
  .split(",")
  .map((s) => s.trim())
  .filter(Boolean);

export default defineConfig({
  worker: {
    name: "watch-agent",
    entrypoint: "./src/index.js",
    compatibilityDate: "2026-12-01",
    compatibilityFlags: ["enable_ctx_exports"],
    workersDev: false,
    previewUrls: false,
    domains: [process.env.AGENT_DOMAIN ?? "agent.abl.dev"],
    exports: {
      WatchRegistry: exports.durableObject({ storage: "sqlite" }),
      WatchAgent: exports.durableObject({ storage: "sqlite" }),
      RealmMonitor: exports.durableObject({ storage: "sqlite" }),
    },
    env: {
      FLEET: bindings.durableObject({ worker: "watch-wifi-list", exportName: "FleetStore" }),
    },
    triggers: [triggers.scheduled({ schedule: "*/2 * * * *" })],
    observability: {
      enabled: true,
      logs: {
        enabled: true,
        headSamplingRate: 1,
        persist: true,
        ...(logDestinations.length ? { destinations: logDestinations } : {}),
      },
      traces: {
        enabled: true,
        headSamplingRate: 1,
        persist: true,
        ...(traceDestinations.length ? { destinations: traceDestinations } : {}),
      },
    },
  },
});
