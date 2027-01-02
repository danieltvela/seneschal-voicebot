import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  effectiveWakeWords,
  isConversationModeToken,
  languageFromSettings,
  modeGuide,
  modeHint,
  modeLabel,
  modeStatus,
  normalizeLanguage,
  parseWakeWords,
  wakeWordFromSettings,
  wakeWordPhrase,
} from "../src/lib/listeningModes";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const read = (path: string) => readFileSync(resolve(root, path), "utf8");

describe("listening mode presentation", () => {
  it("labels all three modes in both languages", () => {
    expect(modeLabel("active", "en")).toBe("Active");
    expect(modeLabel("ambient", "en")).toBe("Ambient");
    expect(modeLabel("ambient_locked", "en")).toBe("Ambient locked");
    expect(modeLabel("active", "es")).toBe("Activo");
    expect(modeLabel("ambient", "es")).toBe("Ambiente");
    expect(modeLabel("ambient_locked", "es")).toBe("Ambiente bloqueado");
  });

  it("recognizes only the stable wire tokens", () => {
    expect(isConversationModeToken("ambient_locked")).toBe(true);
    expect(isConversationModeToken("locked")).toBe(false);
    expect(isConversationModeToken(null)).toBe(false);
  });

  it("shows a missing mode as unavailable instead of guessing Active", () => {
    expect(modeLabel(null, "en")).toBe("Mode unavailable");
    expect(modeLabel(null, "es")).toBe("Modo no disponible");
    expect(modeHint(null, "en", null)).toContain("daemon");
  });

  it("accepts the supported language spellings and defaults to Spanish", () => {
    expect(normalizeLanguage("en")).toBe("en");
    expect(normalizeLanguage("en-US")).toBe("en");
    expect(normalizeLanguage("es-MX")).toBe("es");
    expect(normalizeLanguage(undefined)).toBe("es");
  });

  it("parses, trims and de-duplicates every wake-word alias", () => {
    expect(parseWakeWords(" seneschal, senescal , SENESCHAL,")).toEqual([
      "seneschal",
      "senescal",
    ]);
    expect(effectiveWakeWords("seneschal")).toEqual(["seneschal"]);
    expect(effectiveWakeWords("  ")).toEqual(["seneschal"]);
    expect(effectiveWakeWords(null)).toEqual(["seneschal"]);
  });

  it("never invents a wake word when Settings are unavailable", () => {
    expect(wakeWordFromSettings(null)).toBeNull();
    expect(modeHint("ambient", "en", null)).toContain(
      "the configured wake word",
    );
    expect(modeHint("ambient", "en", null)).not.toContain("seneschal");
    expect(modeHint("ambient", "en", "seneschal,senescal")).toContain(
      '"seneschal" or "senescal"',
    );
  });

  it("renders aliases as a disjunction instead of one comma phrase", () => {
    expect(wakeWordPhrase("seneschal,senescal", "es")).toBe(
      "«seneschal» o «senescal»",
    );
    expect(wakeWordPhrase("seneschal,senescal", "en")).toBe(
      '"seneschal" or "senescal"',
    );
    expect(wakeWordPhrase("seneschal,senescal,mayordomo", "es")).toBe(
      "«seneschal», «senescal» o «mayordomo»",
    );
    expect(wakeWordPhrase("seneschal,senescal,mayordomo", "en")).toBe(
      '"seneschal", "senescal", or "mayordomo"',
    );
    expect(wakeWordPhrase("seneschal", "es")).toBe("«seneschal»");
    expect(wakeWordPhrase("", "en")).toBe('"seneschal"');
  });

  it("reads the effective language and full wake-word list from Settings", () => {
    const snapshot = {
      fields: [
        { key: "language", value: "en" },
        { key: "wake_word", value: "seneschal,senescal" },
      ],
    };
    expect(languageFromSettings(snapshot)).toBe("en");
    expect(wakeWordFromSettings(snapshot)).toBe("seneschal,senescal");
    expect(languageFromSettings(null)).toBe("es");
  });

  it("explains the configured re-entry phrase and secondary-voice behavior", () => {
    const english = modeGuide("en", "seneschal,senescal");
    expect(english.title).toBe("Listening modes");
    const englishText = english.bullets.map((bullet) => bullet.text).join(" ");
    expect(englishText).toContain('Say "seneschal" or "senescal".');
    expect(englishText).toContain("secondary voice");
    expect(englishText).toContain("without switching your session to Active");

    const spanish = modeGuide("es", "seneschal,senescal");
    expect(spanish.title).toBe("Modos de escucha");
    const spanishText = spanish.bullets.map((bullet) => bullet.text).join(" ");
    expect(spanishText).toContain("Di «seneschal» o «senescal».");
    expect(spanishText).toContain("voz secundaria");
    expect(spanishText).toContain("modo activo");
  });

  it("falls back to generic re-entry copy without claiming a default word", () => {
    const guide = modeGuide("en", null);
    const text = guide.bullets.map((bullet) => bullet.text).join(" ");
    expect(text).toContain("the configured wake word");
    expect(text).not.toContain("seneschal");
  });

  it("renders a persistent mode plus hint for the footer", () => {
    expect(modeStatus("active", "en", "seneschal")).toBe(
      "Active — no wake word needed",
    );
    expect(modeStatus("ambient", "en", "seneschal,senescal")).toContain(
      'Ambient — wake word required: "seneschal" or "senescal"',
    );
    expect(modeStatus("ambient_locked", "es", "seneschal")).toContain(
      "Ambiente bloqueado",
    );
  });
});

describe("listening mode discoverability integration", () => {
  it("reuses the guide in onboarding's finish step without a new wizard step", () => {
    const onboarding = read("src/lib/components/Onboarding.svelte");
    expect(onboarding).toContain('import ListeningModeGuide from "./ListeningModeGuide.svelte"');
    const start = onboarding.indexOf('step === "finish"');
    const finish = onboarding.slice(
      start,
      onboarding.indexOf("{#if actionError}", start),
    );
    expect(finish).toContain("<ListeningModeGuide");
    expect(finish).toContain("wakeWordFromSettings");
    expect(onboarding).not.toContain('current_step: "listening"');
  });

  it("shows the guide again in Settings and the mode in the status bar", () => {
    const settings = read("src/lib/components/Settings.svelte");
    expect(settings).toContain("<ListeningModeGuide");
    expect(settings).toContain("wakeWordFromSettings($settings)");
    expect(settings).toContain("languageFromSettings($settings)");

    const statusBar = read("src/lib/components/StatusBar.svelte");
    expect(statusBar).toContain("conversationMode");
    expect(statusBar).toContain("modeStatus");
  });

  it("loads effective Settings at app startup without gating onboarding", () => {
    const app = read("src/App.svelte");
    expect(app).toContain("void loadSettings().catch(() => undefined)");
    const mount = app.slice(
      app.indexOf("onMount(async () => {"),
      app.indexOf("void checkUpdates()"),
    );
    expect(mount).not.toContain("await loadSettings()");
  });
});
