import { expect, it } from "vitest";
import { diagnosticsReport } from "../src/diagnostics";
import type { EngineClient } from "../src/engineClient";
import { losslessState, PluginSettings } from "../src/state";

const settings = { audioPipeline: "auto" } as PluginSettings;
const engine = (diagnostics: () => Promise<string>) => ({ diagnostics }) as unknown as EngineClient;

it("joins the plugin's and the engine's reports", async () => {
  losslessState.lastBridgeError = "no key";
  const report = await diagnosticsReport(engine(async () => "Engine: 1.2.3\n"), settings);
  expect(report).toContain('Plugin settings: {"audioPipeline":"auto"}');
  expect(report).toContain("Last playback error: no key");
  expect(report).toMatch(/\n\nEngine: 1\.2\.3\n$/);
});

it("still reports when the engine is down", async () => {
  const report = await diagnosticsReport(engine(async () => Promise.reject(new Error("Failed to fetch"))), settings);
  expect(report).toContain("Engine: no report (Failed to fetch)");
});
