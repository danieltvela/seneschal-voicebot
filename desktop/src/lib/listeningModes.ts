import type { ConversationModeToken } from "./status";

export type ListeningLanguage = "es" | "en";

interface SettingsLike {
  fields: { key: string; value: unknown }[];
}

/** The project supports Spanish (default) and English UI copy. */
export function normalizeLanguage(value: unknown): ListeningLanguage {
  return typeof value === "string" && value.toLowerCase().startsWith("en")
    ? "en"
    : "es";
}

export function isConversationModeToken(
  value: unknown,
): value is ConversationModeToken {
  return (
    value === "active" || value === "ambient" || value === "ambient_locked"
  );
}

/** Split a raw WAKE_WORD value into aliases, trimming and de-duplicating. */
export function parseWakeWords(value: unknown): string[] {
  if (typeof value !== "string") return [];
  const seen = new Set<string>();
  const words: string[] = [];
  for (const raw of value.split(",")) {
    const word = raw.trim();
    if (!word) continue;
    const key = word.toLocaleLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    words.push(word);
  }
  return words;
}

/** Known blank values fall back to the documented default word. */
export function effectiveWakeWords(value: unknown): string[] {
  const words = parseWakeWords(value);
  return words.length > 0 ? words : ["seneschal"];
}

/**
 * Render the configured aliases as a spoken disjunction.
 *
 * The wake-word gate accepts **any** alias, so `«seneschal, senescal»` (which
 * reads as one phrase) is wrong. Examples: `«seneschal» o «senescal»`,
 * `"seneschal" or "senescal"`, `"seneschal", "senescal", or "mayordomo"`.
 */
export function wakeWordPhrase(
  value: unknown,
  language: ListeningLanguage | string,
): string {
  const english = normalizeLanguage(language) === "en";
  const quoted = effectiveWakeWords(value).map((word) =>
    english ? `"${word}"` : `«${word}»`,
  );
  if (quoted.length === 1) return quoted[0];
  const last = quoted[quoted.length - 1];
  const rest = quoted.slice(0, -1).join(", ");
  if (english && quoted.length > 2) {
    return `${rest}, or ${last}`;
  }
  return `${rest} ${english ? "or" : "o"} ${last}`;
}

/**
 * Read the effective raw WAKE_WORD from a Settings snapshot. `null` means the
 * value is unknown (Settings not loaded); callers must then use generic copy,
 * never guess the default word.
 */
export function wakeWordFromSettings(
  snapshot: SettingsLike | null | undefined,
): string | null {
  const field = snapshot?.fields.find((candidate) => candidate.key === "wake_word");
  return field && typeof field.value === "string" ? field.value : null;
}

export function languageFromSettings(
  snapshot: SettingsLike | null | undefined,
): ListeningLanguage {
  const field = snapshot?.fields.find(
    (candidate) => candidate.key === "language",
  );
  return normalizeLanguage(field?.value);
}

/** Stable plain-language label, including a missing-mode fallback. */
export function modeLabel(
  value: ConversationModeToken | string | null | undefined,
  language: ListeningLanguage | string,
): string {
  const english = normalizeLanguage(language) === "en";
  switch (value) {
    case "active":
      return english ? "Active" : "Activo";
    case "ambient":
      return english ? "Ambient" : "Ambiente";
    case "ambient_locked":
      return english ? "Ambient locked" : "Ambiente bloqueado";
    default:
      return english ? "Mode unavailable" : "Modo no disponible";
  }
}

/** One-line hint that explains what the mode means for the main user. */
export function modeHint(
  value: ConversationModeToken | string | null | undefined,
  language: ListeningLanguage | string,
  wakeWord: unknown,
): string {
  const english = normalizeLanguage(language) === "en";
  switch (value) {
    case "active":
      return english ? "no wake word needed" : "sin palabra de activación";
    case "ambient":
    case "ambient_locked": {
      const words =
        wakeWord === null || wakeWord === undefined
          ? english
            ? "the configured wake word"
            : "la palabra de activación configurada"
          : wakeWordPhrase(wakeWord, language);
      return english ? `wake word required: ${words}` : `requiere palabra: ${words}`;
    }
    default:
      return english
        ? "waiting for the daemon"
        : "esperando al daemon";
  }
}

/** Persistent footer text: mode label plus its plain-language hint. */
export function modeStatus(
  value: ConversationModeToken | string | null | undefined,
  language: ListeningLanguage | string,
  wakeWord: unknown,
): string {
  return `${modeLabel(value, language)} — ${modeHint(value, language, wakeWord)}`;
}

export interface ModeGuideBullet {
  term: string;
  text: string;
}

export interface ModeGuide {
  title: string;
  intro: string;
  bullets: ModeGuideBullet[];
}

/** Shared onboarding/Settings explanation. Copy only — never spoken. */
export function modeGuide(
  language: ListeningLanguage | string,
  wakeWord: unknown,
): ModeGuide {
  const english = normalizeLanguage(language) === "en";
  const entry =
    wakeWord === null || wakeWord === undefined
      ? english
        ? "the configured wake word"
        : "la palabra de activación configurada"
      : wakeWordPhrase(wakeWord, language);
  if (english) {
    return {
      title: "Listening modes",
      intro: "Seneschal responds differently depending on its mode.",
      bullets: [
        {
          term: "Active",
          text: "Responds to the main user's voice without a wake word.",
        },
        {
          term: "Ambient",
          text: "Switches on automatically after silence or other voices. It only responds to the wake word.",
        },
        {
          term: "Ambient locked",
          text: "You asked for Ambient mode explicitly. It behaves like Ambient until you return to Active.",
        },
        {
          term: "Return to Active",
          text: `Say ${entry}.`,
        },
        {
          term: "Other voices",
          text: "A secondary voice that says the wake word gets a response without switching your session to Active.",
        },
      ],
    };
  }
  return {
    title: "Modos de escucha",
    intro: "Seneschal responde de forma distinta según el modo.",
    bullets: [
      {
        term: "Activo",
        text: "Responde a la voz del usuario principal sin palabra de activación.",
      },
      {
        term: "Ambiente",
        text: "Se activa automáticamente tras silencio o voces de otras personas. Solo responde a la palabra de activación.",
      },
      {
        term: "Ambiente bloqueado",
        text: "Lo pediste explícitamente. Se comporta como Ambiente hasta que vuelvas al modo activo.",
      },
      {
        term: "Volver al modo activo",
        text: `Di ${entry}.`,
      },
      {
        term: "Otras voces",
        text: "Una voz secundaria que diga la palabra de activación recibe respuesta sin cambiar tu sesión al modo activo.",
      },
    ],
  };
}
