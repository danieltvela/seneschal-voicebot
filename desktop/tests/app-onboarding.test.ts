import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const app = readFileSync(resolve(root, "src/App.svelte"), "utf8");
const onboarding = readFileSync(
  resolve(root, "src/lib/components/Onboarding.svelte"),
  "utf8",
);

function sliceBetween(source: string, start: string, end: string): string {
  const from = source.indexOf(start);
  expect(from).toBeGreaterThan(-1);
  const to = source.indexOf(end, from + start.length);
  expect(to).toBeGreaterThan(from);
  return source.slice(from + start.length, to);
}

/** Extract a function body, tracking braces so nested blocks stay complete. */
function functionBody(source: string, name: string): string {
  const match = new RegExp(`(?:async\\s+)?function\\s+${name}\\s*\\(`).exec(source);
  expect(match).not.toBeNull();
  const open = source.indexOf("{", match!.index);
  expect(open).toBeGreaterThan(-1);
  let depth = 0;
  for (let index = open; index < source.length; index += 1) {
    if (source[index] === "{") depth += 1;
    if (source[index] === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(open + 1, index);
    }
  }
  throw new Error(`unclosed function body for ${name}`);
}

const nav = sliceBetween(app, '<nav aria-label="App views">', "</nav>");
const normalStart = app.indexOf("{:else}", app.indexOf("{:else if wizardOpen}"));
const normalBranch = app.slice(normalStart, app.indexOf("</main>", normalStart));
const wizardBranch = app.slice(
  app.indexOf("{:else if wizardOpen}"),
  normalStart,
);

describe("desktop first-run onboarding presentation (issue #40)", () => {
  it("has no setup route in the main navigation", () => {
    for (const label of ["Chat", "Status", "Settings", "Models", "Audio"]) {
      expect(nav).toContain(label);
    }
    expect(nav).not.toContain("Setup");
    expect(nav).not.toMatch(/wizard/i);
    expect(nav).not.toContain("onboardingState");
    expect(nav).not.toMatch(/\{#if/);
    expect(app).not.toContain('view === "wizard"');
    expect(app).not.toMatch(/type View =[^;]*wizard/);
  });

  it("renders the wizard full-screen without the normal chrome", () => {
    expect(wizardBranch).toContain("<Onboarding");
    expect(wizardBranch).not.toContain("<header");
    expect(wizardBranch).not.toContain('aria-label="App views"');
    expect(wizardBranch).not.toContain("<StatusBar");

    expect(normalBranch).toContain("<header");
    expect(normalBranch).toContain('aria-label="App views"');
    expect(normalBranch).toContain("<StatusBar />");
    expect(normalBranch).not.toContain("<Onboarding");
  });

  it("resolves the marker before first paint of the normal shell", () => {
    const loading = app.indexOf("{#if !onboardingReady}");
    const wizard = app.indexOf("{:else if wizardOpen}");
    expect(loading).toBeGreaterThan(-1);
    expect(loading).toBeLessThan(wizard);

    const mount = sliceBetween(app, "onMount(async () => {", "\n  });");
    expect(mount).toContain("loadOnboardingState");
    expect(mount).toContain("shouldAutoOpenOnboarding");
    expect(mount).toMatch(/finally\s*\{[\s\S]*onboardingReady = true;/);
  });

  it("exits the flow on both completion and cancel", () => {
    const complete = functionBody(app, "completeWizard");
    expect(complete).toMatch(/wizardOpen = false/);
    expect(complete).toMatch(/view = "chat"/);

    const close = functionBody(app, "closeWizard");
    expect(close).toMatch(/wizardOpen = false/);
    expect(close).not.toContain("abandonOnboarding");

    // The child stays the single owner of durable abandon persistence.
    expect(app).not.toContain("abandonOnboarding");
    const abandon = functionBody(onboarding, "abandon");
    const persist = abandon.indexOf("await abandonOnboarding()");
    expect(persist).toBeGreaterThan(-1);
    expect(persist).toBeLessThan(abandon.indexOf("onAbandon()"));
  });

  it("keeps Settings as the sole manual re-entry point", () => {
    expect(normalBranch).toContain("<Settings onRunSetup={openWizard}");
    const open = functionBody(app, "openWizard");
    const begin = open.indexOf("await beginOnboarding()");
    expect(begin).toBeGreaterThan(-1);
    expect(begin).toBeLessThan(open.indexOf("wizardOpen = true"));
    expect(open).not.toMatch(/\bview\s*=/);
  });

  it("adds the mode guide only as Finish content (issue #5)", () => {
    const finish = sliceBetween(onboarding, 'step === "finish"', "{#if actionError}");
    expect(finish).toContain("<ListeningModeGuide");
    expect(finish).toContain("wakeWordFromSettings($settings)");
    expect(onboarding).toContain('import ListeningModeGuide from "./ListeningModeGuide.svelte"');
  });

  it("lets the user exit or retry when setup initialization fails", () => {
    // A failed bootstrap used to render only the error text, trapping the user
    // in the full-screen flow because the normal navigation was unmounted.
    const errorBranch = sliceBetween(
      onboarding,
      "{:else if loadError}",
      "{:else if draft && onboardingState}",
    );
    expect(errorBranch).toContain("{loadError}");
    expect(errorBranch).toContain("{actionError}");
    expect(errorBranch).toContain("onclick={abandon}");
    expect(errorBranch).toMatch(/>\s*Cancel\s*</);
    expect(errorBranch).toContain("onclick={initialize}");
    expect(errorBranch).toMatch(/>\s*Retry\s*</);

    // Cancel persists the abandon before handing control back to the shell,
    // which then unmounts the flow (and exposes no Setup nav entry).
    const abandon = functionBody(onboarding, "abandon");
    const persist = abandon.indexOf("await abandonOnboarding()");
    expect(persist).toBeGreaterThan(-1);
    expect(persist).toBeLessThan(abandon.indexOf("onAbandon()"));
    expect(abandon).toMatch(/catch\s*\([^)]*\)\s*\{[\s\S]*actionError\s*=/);

    // Retry re-runs the same bootstrap and clears the failure state first.
    const init = functionBody(onboarding, "initialize");
    expect(init).toMatch(/loadError = null/);
    expect(init).toContain("loadOnboardingState");
    expect(init).toMatch(/catch\s*\([^)]*\)\s*\{[\s\S]*loadError\s*=/);
    expect(init).toMatch(/finally\s*\{[\s\S]*loading = false;/);
    expect(onboarding).toMatch(
      /onMount\(\(\)\s*=>\s*\{\s*void initialize\(\);\s*\}\)/,
    );
  });
});
